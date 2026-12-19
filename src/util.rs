//! Shared paths, logging, config and small utilities.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn now_i() -> i64 {
    now() as i64
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn local_appdata() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("AppData").join("Local"))
}

pub fn appdata() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"))
}

#[derive(Clone)]
pub struct Cfg {
    /// Data dir of the Rust build (guard/lane/logs/state).
    pub data_dir: PathBuf,
    /// Original openhop data dir (settings and OpenCode paths live here).
    pub shared_dir: PathBuf,
    pub guard_dir: PathBuf,
    pub lane_dir: PathBuf,
    pub keeper_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub guard_state_file: PathBuf,
    pub guard_log_file: PathBuf,
    pub keeper_log_file: PathBuf,
    pub startup_log: PathBuf,
    pub tray_log: PathBuf,
    pub settings_file: PathBuf,
    pub egress_config_file: PathBuf,
    pub epoch_file: PathBuf,
    pub pause_file: PathBuf,
    pub warp_leak_file: PathBuf,
    pub last_edge_file: PathBuf,
    pub edge_reroll_file: PathBuf,
    pub rotation_gate_file: PathBuf,
    pub helper_pause_file: PathBuf,
    pub strict_flag: PathBuf,
    pub heartbeat_guard: PathBuf,
    pub heartbeat_keeper: PathBuf,
    pub kick_file: PathBuf,
    pub rescue_file: PathBuf,
    pub newip_file: PathBuf,
    pub ip_probe_file: PathBuf,
    pub ip_probe_dir: PathBuf,
    pub ip_probe_log: PathBuf,
    pub chat_moves_file: PathBuf,
    pub handoff_dir: PathBuf,
    pub continue_dir: PathBuf,
    pub resume_result_file: PathBuf,
    pub tor_dir: PathBuf,
    pub tor_data_dir: PathBuf,
    pub tor_pid_file: PathBuf,
    pub tor_log: PathBuf,
    pub proxy_log: PathBuf,
    pub proxy_status_file: PathBuf,
    pub openhop_off_file: PathBuf,
    pub edge_override_file: PathBuf,
    pub proxy_index_file: PathBuf,
    pub pacing_db: PathBuf,
    pub opencode_data_dir: PathBuf,
    pub opencode_log: PathBuf,
    pub opencode_cli: Option<PathBuf>,
    pub warp_cli: Option<PathBuf>,
    pub service_port: u16,
    pub upstream_socks: String,
}

impl Cfg {
    pub fn init(data_dir: PathBuf, service_port: u16, upstream_socks: String) -> std::io::Result<Cfg> {
        let shared_dir = local_appdata().join("openhop");
        let guard_dir = data_dir.join("guard");
        let lane_dir = data_dir.join("lane");
        let keeper_dir = data_dir.join("keeper");
        let logs_dir = data_dir.join("logs");
        for d in [&data_dir, &guard_dir, &lane_dir, &keeper_dir, &logs_dir] {
            fs::create_dir_all(d)?;
        }
        // Test hook: point the OpenCode data/log lookups at a scratch folder instead of the real one.
        let opencode_data_dir = std::env::var_os("DEEPSEEK_HEAVEN_OPENCODE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".local").join("share").join("opencode"));
        let _ = std::fs::create_dir_all(&opencode_data_dir);
        let opencode_log = std::env::var_os("DEEPSEEK_HEAVEN_OPENCODE_LOG")
            .map(PathBuf::from)
            .unwrap_or_else(|| opencode_data_dir.join("log").join("opencode.log"));
        let proxied = Cfg {
            data_dir: data_dir.clone(),
            shared_dir: shared_dir.clone(),
            guard_dir: guard_dir.clone(),
            lane_dir: lane_dir.clone(),
            keeper_dir: keeper_dir.clone(),
            logs_dir: logs_dir.clone(),
            guard_state_file: guard_dir.join("state.json"),
            guard_log_file: guard_dir.join("guard.log"),
            keeper_log_file: keeper_dir.join("keeper.log"),
            startup_log: logs_dir.join("startup.log"),
            tray_log: logs_dir.join("tray.log"),
            settings_file: {
                let own = data_dir.join("app_settings.json");
                let shared = shared_dir.join("app_settings.json");
                if !own.is_file() && shared.is_file() {
                    let _ = fs::copy(&shared, &own);
                }
                own
            },
            egress_config_file: lane_dir.join("egress_mode.json"),
            epoch_file: lane_dir.join("egress_epoch"),
            pause_file: data_dir.join("keeper.pause"),
            warp_leak_file: lane_dir.join("warp_leak.json"),
            last_edge_file: lane_dir.join("last_edge.txt"),
            edge_reroll_file: lane_dir.join("edge_reroll"),
            rotation_gate_file: guard_dir.join("rotation_gate.json"),
            helper_pause_file: guard_dir.join("helper_pause.json"),
            strict_flag: lane_dir.join("strict_proxy.flag"),
            heartbeat_guard: guard_dir.join("heartbeat.txt"),
            heartbeat_keeper: keeper_dir.join("heartbeat.txt"),
            kick_file: guard_dir.join("kick"),
            rescue_file: guard_dir.join("rescue"),
            newip_file: guard_dir.join("newip"),
            ip_probe_file: guard_dir.join("ip_probe.json"),
            ip_probe_dir: guard_dir.join("ip-test"),
            ip_probe_log: guard_dir.join("ip_probe.log"),
            chat_moves_file: guard_dir.join("chat_moves.json"),
            handoff_dir: guard_dir.join("handoff"),
            continue_dir: guard_dir.join("continue"),
            resume_result_file: guard_dir.join("resume_result.json"),
            tor_dir: data_dir.join("tor"),
            tor_data_dir: data_dir.join("tor").join("data"),
            tor_pid_file: data_dir.join("tor").join("tor.pid"),
            tor_log: logs_dir.join("tor.log"),
            proxy_log: logs_dir.join("proxy.log"),
            proxy_status_file: lane_dir.join("proxy_status.json"),
            openhop_off_file: lane_dir.join("openhop_off.json"),
            edge_override_file: lane_dir.join("edge_override.txt"),
            proxy_index_file: lane_dir.join("custom_proxy_index.txt"),
            pacing_db: data_dir.join("pacing.db"),
            opencode_data_dir,
            opencode_log,
            opencode_cli: None,
            warp_cli: None,
            service_port,
            upstream_socks,
        };
        Ok(proxied)
    }
}

pub fn ensure_parent(path: &Path) {
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
}

/// Append a timestamped line with simple size rotation (1 MB).
pub fn append_log(path: &Path, msg: &str) {
    ensure_parent(path);
    const MAX: u64 = 1_048_576;
    if let Ok(md) = fs::metadata(path) {
        if md.len() > MAX {
            let bak = path.with_extension(format!(
                "{}.1",
                path.extension().and_then(|e| e.to_str()).unwrap_or("log")
            ));
            let _ = fs::remove_file(&bak);
            let _ = fs::rename(path, &bak);
        }
    }
    let (y, mo, d, h, mi, s) = local_time_parts();
    let line = format!("{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} {msg}\n");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
    let _ = (y, &d);
}

/// Local time parts: (year, month, day, hour, minute, second) using GetLocalTime.
pub fn local_time_parts() -> (i32, u32, u32, u32, u32, u32) {
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    extern "system" {
        fn GetLocalTime(lp: *mut SystemTime);
    }
    let mut st = SystemTime {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    unsafe { GetLocalTime(&mut st) };
    (st.year as i32, st.month as u32, st.day as u32, st.hour as u32, st.minute as u32, st.second as u32)
}

pub fn fmt_local_hhmm(epoch: f64) -> String {
    if epoch <= 0.0 {
        return "?".to_string();
    }
    let secs = epoch as i64;
    // Convert Unix seconds to local HH:MM via the Win32 timezone APIs.
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct SysTime {
        year: u16,
        month: u16,
        dow: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        ms: u16,
    }
    extern "system" {
        fn FileTimeToSystemTime(ft: *const FileTime, st: *mut SysTime) -> i32;
        fn SystemTimeToFileTime(st: *const SysTime, ft: *mut FileTime) -> i32;
        fn FileTimeToLocalFileTime(ft: *const FileTime, lft: *mut FileTime) -> i32;
    }
    // Unix epoch -> FILETIME = (unix + 11644473600) * 10_000_000
    let ft100 = (secs + 11_644_473_600i64) * 10_000_000i64;
    let ft = FileTime { low: (ft100 & 0xffff_ffff) as u32, high: (ft100 >> 32) as u32 };
    unsafe {
        let mut st: SysTime = std::mem::zeroed();
        if FileTimeToSystemTime(&ft, &mut st) == 0 {
            return "?".into();
        }
        let mut lft = FileTime { low: 0, high: 0 };
        if FileTimeToLocalFileTime(&ft, &mut lft) == 0 {
            return "?".into();
        }
        let mut lst: SysTime = std::mem::zeroed();
        if FileTimeToSystemTime(&lft, &mut lst as *mut SysTime) == 0 {
            return "?".into();
        }
        format!("{:02}:{:02}", lst.hour, lst.minute)
    }
}

pub fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// How long a rotation gate stays valid without a guard heartbeat refresh.
pub const ROTATION_GATE_TTL: i64 = 120;

fn num_i64(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// Seconds left on the rotation gate (0 when OpenCode traffic is not paused).
pub fn rotation_gate_remaining(cfg: &Cfg) -> i64 {
    let Some(v) = read_json(&cfg.rotation_gate_file) else {
        return 0;
    };
    let until = v.get("until").map(num_i64).unwrap_or(0);
    (until - now_i()).max(0)
}

pub fn rotation_gate_active(cfg: &Cfg) -> bool {
    rotation_gate_remaining(cfg) > 0
}

/// Pause OpenCode-host traffic through the proxy while an address rotation is pending/running.
pub fn rotation_gate_on(cfg: &Cfg, reason: &str) {
    let t = now_i();
    let since = read_json(&cfg.rotation_gate_file)
        .and_then(|v| v.get("since").map(num_i64))
        .filter(|s| *s > 0 && t - *s < 600)
        .unwrap_or(t);
    let v = serde_json::json!({
        "since": since,
        "until": t + ROTATION_GATE_TTL,
        "reason": reason,
    });
    write_json(&cfg.rotation_gate_file, &v);
}

/// Keep an armed gate alive while the guard is still working (called from its heartbeat).
pub fn rotation_gate_refresh(cfg: &Cfg) {
    // Never revive an expired gate (its helper watchdog may already have resumed).
    if rotation_gate_remaining(cfg) <= 0 {
        return;
    }
    let Some(mut v) = read_json(&cfg.rotation_gate_file) else {
        return;
    };
    if let Some(o) = v.as_object_mut() {
        o.insert("until".into(), serde_json::json!(now_i() + ROTATION_GATE_TTL));
        write_json(&cfg.rotation_gate_file, &v);
    }
}

pub fn rotation_gate_off(cfg: &Cfg) {
    let _ = fs::remove_file(&cfg.rotation_gate_file);
}

pub fn write_json(path: &Path, value: &Value) {
    ensure_parent(path);
    if let Ok(text) = serde_json::to_string(value) {
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, text.as_bytes()).is_ok() {
            let _ = fs::rename(&tmp, path);
        } else {
            let _ = fs::write(path, text.as_bytes());
        }
    }
}

pub fn write_text(path: &Path, text: &str) {
    ensure_parent(path);
    let _ = fs::write(path, text.as_bytes());
}

pub fn read_text(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

// ---------------------------------------------------------------- settings / egress

pub fn setting_bool(settings_file: &Path, key: &str, default: bool) -> bool {
    read_json(settings_file)
        .and_then(|v| v.get(key).and_then(|x| x.as_bool()))
        .unwrap_or(default)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EgressConfig {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_scope")]
    pub warp_scope: String,
    #[serde(default = "default_custom")]
    pub custom_proxy: String,
    #[serde(default = "default_custom_type")]
    pub custom_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_tor_until: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_tor_since: Option<f64>,
}

fn default_mode() -> String {
    "warp".into()
}
fn default_scope() -> String {
    "isolated".into()
}
fn default_custom() -> String {
    "127.0.0.1:10808".into()
}
fn default_custom_type() -> String {
    "socks5".into()
}

impl Default for EgressConfig {
    fn default() -> Self {
        EgressConfig {
            mode: default_mode(),
            warp_scope: default_scope(),
            custom_proxy: default_custom(),
            custom_type: default_custom_type(),
            vpn_id: None,
            auto_tor_until: None,
            auto_tor_since: None,
        }
    }
}

pub fn get_egress(cfg: &Cfg) -> EgressConfig {
    read_json(&cfg.egress_config_file)
        .and_then(|v| serde_json::from_value::<EgressConfig>(v).ok())
        .unwrap_or_default()
}

pub fn save_egress(cfg: &Cfg, e: &EgressConfig) {
    if let Ok(v) = serde_json::to_value(e) {
        write_json(&cfg.egress_config_file, &v);
    }
}

pub fn egress_mode(cfg: &Cfg) -> String {
    get_egress(cfg).mode.to_lowercase()
}

pub fn current_warp_scope(cfg: &Cfg) -> String {
    let s = get_egress(cfg).warp_scope.to_lowercase();
    if s == "tun" { "tun".into() } else { "isolated".into() }
}

pub fn next_free_reset(now: f64) -> f64 {
    (((now / 86400.0).floor() + 1.0) * 86400.0 + 3900.0).floor()
}

/// The /64 prefix (canonical) of an IPv6 address, or the address itself for IPv4.
pub fn normalize_block(addr: &str) -> String {
    let clean = addr.trim().split('%').next().unwrap_or("").trim();
    if clean.is_empty() {
        return String::new();
    }
    if !clean.contains(':') {
        return clean.to_string();
    }
    let parsed: Result<std::net::Ipv6Addr, _> = clean.parse();
    match parsed {
        Ok(v6) => {
            let seg = v6.segments();
            let raw = format!("{:x}:{:x}:{:x}:{:x}::", seg[0], seg[1], seg[2], seg[3]);
            raw.parse::<std::net::Ipv6Addr>()
                .map(|a| a.to_string())
                .unwrap_or(raw)
        }
        Err(_) => String::new(),
    }
}

pub fn is_cloudflare_v6(addr: &str) -> bool {
    let clean = addr.trim().split('%').next().unwrap_or("").trim();
    match clean.parse::<std::net::Ipv6Addr>() {
        Ok(v6) => {
            let s = v6.segments();
            let first = s[0];
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || (first & 0xffc0) == 0xfe80 {
                return false;
            }
            // Cloudflare ranges seen from WARP: 2606:4700::/32, 2a09::/16 (and 2606:... generally)
            first == 0x2606 || first == 0x2a09 || s[0] == 0x2606 || (s[0] & 0xff00) == 0x2600
        }
        Err(_) => clean.parse::<std::net::Ipv4Addr>().is_ok() && is_cloudflare_v4(clean),
    }
}

pub fn is_cloudflare_v4(addr: &str) -> bool {
    let Ok(ip) = addr.parse::<std::net::Ipv4Addr>() else { return false };
    let o = ip.octets();
    // Common Cloudflare ranges: 104.16.0.0/13, 104.24.0.0/14, 172.64.0.0/13, 162.158.0.0/15, 188.114.96.0/20, 173.245.48.0/20
    (o[0] == 104 && (16..=31).contains(&o[1]))
        || (o[0] == 172 && (64..=71).contains(&o[1]))
        || (o[0] == 162 && (o[1] == 158 || o[1] == 159))
        || (o[0] == 188 && o[1] == 114 && (96..=111).contains(&o[2]))
        || (o[0] == 173 && o[1] == 245 && (48..=63).contains(&o[2]))
        || (o[0] == 103 && (o[1] == 21 || o[1] == 22 || o[1] == 31))
        || (o[0] == 141 && o[1] == 101 && (64..=127).contains(&o[2]))
        || (o[0] == 108 && o[1] == 162 && (192..=255).contains(&o[2]))
        || (o[0] == 190 && o[1] == 93 && (240..=255).contains(&o[2]))
        || (o[0] == 197 && o[1] == 234 && (240..=255).contains(&o[2]))
        || (o[0] == 198 && o[1] == 41 && (128..=255).contains(&o[2]))
        || (o[0] == 131 && o[1] == 0 && (72..=75).contains(&o[2]))
}

/// A tiny in-memory log throttle to avoid spamming notifications.
pub fn notify_throttle(key: &str, seconds: f64) -> bool {
    static MAP: OnceLock<Mutex<BTreeMap<String, f64>>> = OnceLock::new();
    let m = MAP.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut g = m.lock().unwrap();
    let now = now();
    if let Some(t) = g.get(key) {
        if now - *t < seconds {
            return false;
        }
    }
    g.insert(key.to_string(), now);
    true
}

pub struct Logger {
    pub path: PathBuf,
}

impl Logger {
    pub fn new(path: PathBuf) -> Self {
        Logger { path }
    }
    pub fn log(&self, msg: &str) {
        append_log(&self.path, msg);
    }
}
