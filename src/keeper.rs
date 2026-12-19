//! DeepSeek Heaven keeper: heartbeat, proxy watchdog and Cloudflare WARP health / leak repair.

use std::fs;
use std::thread;
use std::time::Duration;

use crate::net::local_port_open;

use crate::proxy;
use crate::util::{append_log, egress_mode, now, Cfg};
use crate::warp::{
    apply_warp_mode, clear_keeper_pause, find_warp_cli, get_warp_protocol, keeper_paused,
    record_warp_path, run_warp, trace_warp_path, warp_status, ensure_warp_protocol,
};
use crate::win;

const TICK_SECONDS: u64 = 45;
const PROXY_WATCH_SECONDS: u64 = 3;
const PATH_CHECK_SECONDS: u64 = 20;
const PATH_REPAIR_GAP: f64 = 120.0;

fn heartbeat(cfg: &Cfg) {
    let _ = fs::write(&cfg.heartbeat_keeper, crate::util::now_i().to_string());
}

fn port_listening(port: u16) -> bool {
    local_port_open("127.0.0.1", port, Duration::from_millis(800))
}

fn proxy_watchdog(cfg: Cfg, port: u16) {
    let mut bind_failing = false;
    loop {
        if !port_listening(port) {
            match proxy::start_proxy_server(&cfg, port) {
                Ok(bound) => {
                    append_log(
                        &cfg.keeper_log_file,
                        &format!("desktop/service proxy listening on 127.0.0.1:{bound}"),
                    );
                    bind_failing = false;
                }
                Err(e) => {
                    if !bind_failing {
                        append_log(
                            &cfg.keeper_log_file,
                            &format!("service proxy bind failed on port {port}: {e} (retrying)"),
                        );
                        bind_failing = true;
                    }
                }
            }
        }
        thread::sleep(Duration::from_secs(PROXY_WATCH_SECONDS));
    }
}

fn repair_leaking_warp(cfg: &Cfg, warp_bin: &str) -> bool {
    let steps: [(&str, &[&[&str]]); 2] = [
        ("reconnecting WARP", &[&["disconnect"], &["connect"]]),
        (
            "resetting the WARP tunnel",
            &[
                &["disconnect"],
                &["tunnel", "endpoint", "reset"],
                &["tunnel", "rotate-keys"],
                &["connect"],
            ],
        ),
    ];
    for (label, cmds) in steps {
        append_log(&cfg.keeper_log_file, &format!("WARP leak repair: {label}"));
        for cmd in cmds {
            run_warp(cmd, Some(warp_bin), Duration::from_secs(15));
            if *cmd == ["disconnect"] {
                thread::sleep(Duration::from_secs(1));
            }
        }
        if crate::util::current_warp_scope(cfg) == "isolated" {
            apply_warp_mode(cfg, "isolated", Some(warp_bin));
        }
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(1500));
            let (connected, _, _) = warp_status(Some(warp_bin));
            if !connected {
                continue;
            }
            let info = trace_warp_path(cfg, 6.0);
            if !info.is_empty() {
                record_warp_path(cfg, &info);
            }
            if matches!(info.get("warp").map(|s| s.as_str()), Some("on") | Some("plus")) {
                append_log(
                    &cfg.keeper_log_file,
                    "WARP leak repair: fixed, traffic goes through WARP again",
                );
                return true;
            }
            if info.get("warp").map(|s| s.as_str()) == Some("off") {
                break;
            }
        }
    }
    append_log(
        &cfg.keeper_log_file,
        "WARP leak repair: still not fixed. OpenCode is blocked instead of using your own IP. \
         Try 'Repair WARP' or restart Cloudflare WARP.",
    );
    false
}

fn warp_path_watch(cfg: Cfg, warp_bin: String) {
    thread::sleep(Duration::from_secs(10));
    let mut leaks = 0u32;
    let mut last_repair = 0.0f64;
    let mut reported = false;
    loop {
        if matches!(egress_mode(&cfg).as_str(), "warp" | "clean") && !keeper_paused(&cfg) {
            let (connected, _, _) = warp_status(Some(&warp_bin));
            let info = if connected {
                trace_warp_path(&cfg, 6.0)
            } else {
                Default::default()
            };
            if !info.is_empty() {
                record_warp_path(&cfg, &info);
            }
            if info.get("warp").map(|s| s.as_str()) == Some("off") {
                leaks += 1;
                if !reported {
                    reported = true;
                    append_log(
                        &cfg.keeper_log_file,
                        "WARP says Connected, but traffic is leaving with your own IP (warp=off). \
                         Blocking OpenCode traffic and repairing WARP.",
                    );
                }
                if leaks >= 2 && now() - last_repair >= PATH_REPAIR_GAP && !keeper_paused(&cfg) {
                    last_repair = now();
                    if repair_leaking_warp(&cfg, &warp_bin) {
                        leaks = 0;
                        reported = false;
                    }
                }
            } else if matches!(info.get("warp").map(|s| s.as_str()), Some("on") | Some("plus")) {
                if reported {
                    append_log(&cfg.keeper_log_file, "traffic goes through WARP again");
                }
                leaks = 0;
                reported = false;
            }
        }
        thread::sleep(Duration::from_secs(PATH_CHECK_SECONDS));
    }
}

/// Make sure WARP is connected in the configured scope. Never touches an already-connected tunnel.
pub fn ensure_connected(cfg: &Cfg, warp_bin: Option<&str>) -> bool {
    let Some(warp_bin) = warp_bin else { return false };
    let scope = crate::util::current_warp_scope(cfg);
    let (connected, mode, raw) = warp_status(Some(warp_bin));
    if connected {
        return true;
    }
    let raw_lower = raw.to_lowercase();
    if raw_lower.contains("connecting") {
        for _ in 0..8 {
            thread::sleep(Duration::from_secs(1));
            let (connected, _, _) = warp_status(Some(warp_bin));
            if connected {
                return true;
            }
            let (_, _, raw) = warp_status(Some(warp_bin));
            if !raw.to_lowercase().contains("connecting") {
                break;
            }
        }
    }
    if keeper_paused(cfg) {
        return false;
    }
    let mode_l = mode.to_lowercase();
    if scope == "isolated" {
        if !mode_l.contains("proxy") {
            apply_warp_mode(cfg, "isolated", Some(warp_bin));
        } else {
            ensure_warp_protocol("masque", Some(warp_bin));
        }
        run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));
        for _ in 0..8 {
            thread::sleep(Duration::from_secs(1));
            if warp_status(Some(warp_bin)).0 {
                return true;
            }
        }
        if keeper_paused(cfg) {
            return false;
        }
        append_log(
            &cfg.keeper_log_file,
            "isolated tunnel disconnected - rotating keys & reconnecting",
        );
        run_warp(&["tunnel", "endpoint", "reset"], Some(warp_bin), Duration::from_secs(15));
        run_warp(&["tunnel", "rotate-keys"], Some(warp_bin), Duration::from_secs(15));
        apply_warp_mode(cfg, "isolated", Some(warp_bin));
        run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));
        for _ in 0..8 {
            thread::sleep(Duration::from_secs(1));
            if warp_status(Some(warp_bin)).0 {
                return true;
            }
        }
        let raw_check = raw.to_lowercase();
        if (raw_check.contains("registration missing") || raw_check.contains("not registered"))
            && !keeper_paused(cfg)
        {
            append_log(
                &cfg.keeper_log_file,
                "registration missing - registering fresh WARP client",
            );
            run_warp(&["registration", "new"], Some(warp_bin), Duration::from_secs(15));
            apply_warp_mode(cfg, "isolated", Some(warp_bin));
            run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));
            thread::sleep(Duration::from_secs(3));
        }
        return warp_status(Some(warp_bin)).0;
    }

    // Full TUN scope.
    if !mode_l.contains("warp") {
        run_warp(&["mode", "warp"], Some(warp_bin), Duration::from_secs(10));
    }
    if get_warp_protocol(Some(warp_bin)) == "verbose" {
        let _ = &raw_lower;
    }
    run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));
    for _ in 0..8 {
        thread::sleep(Duration::from_secs(1));
        if warp_status(Some(warp_bin)).0 {
            return true;
        }
    }
    if keeper_paused(cfg) {
        return false;
    }
    append_log(
        &cfg.keeper_log_file,
        "TUN tunnel disconnected - rotating keys & reconnecting",
    );
    run_warp(&["tunnel", "endpoint", "reset"], Some(warp_bin), Duration::from_secs(15));
    run_warp(&["tunnel", "rotate-keys"], Some(warp_bin), Duration::from_secs(15));
    run_warp(&["mode", "warp"], Some(warp_bin), Duration::from_secs(10));
    run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));
    for _ in 0..8 {
        thread::sleep(Duration::from_secs(1));
        if warp_status(Some(warp_bin)).0 {
            return true;
        }
    }
    let raw_check = raw.to_lowercase();
    if (raw_check.contains("registration missing") || raw_check.contains("not registered"))
        && !keeper_paused(cfg)
    {
        append_log(
            &cfg.keeper_log_file,
            "registration missing - registering fresh TUN client",
        );
        run_warp(&["registration", "new"], Some(warp_bin), Duration::from_secs(15));
        run_warp(&["mode", "warp"], Some(warp_bin), Duration::from_secs(10));
        run_warp(&["connect"], Some(warp_bin), Duration::from_secs(15));
        thread::sleep(Duration::from_secs(4));
    }
    warp_status(Some(warp_bin)).0
}

/// One-shot repair requested from the UI: reconnect WARP and verify the path.
pub fn repair_now(cfg: &Cfg) -> (bool, String) {
    let Some(warp_bin) = find_warp_cli() else {
        return (false, "Cloudflare WARP isn't installed".into());
    };
    clear_keeper_pause(cfg);
    if repair_leaking_warp(cfg, &warp_bin) {
        return (true, "WARP repaired — traffic goes through WARP again".into());
    }
    let ok = ensure_connected(cfg, Some(&warp_bin));
    if ok {
        (true, "WARP reconnected".into())
    } else {
        (false, "WARP still isn't connected — try again in a minute or restart WARP".into())
    }
}

/// Standalone keeper process (`--keeper`): own mutex, honours the master off switch.
pub fn run_keeper(cfg: Cfg) -> i32 {
    if cfg.openhop_off_file.is_file() {
        return 0;
    }
    if !win::acquire_single_instance("deepseek-heaven-Keeper") {
        return 0;
    }
    keeper_loop(cfg)
}

/// Keeper loop without its own mutex (used in-process by the tray/service supervisor).
pub fn keeper_loop(cfg: Cfg) -> i32 {
    let warp_bin = find_warp_cli();
    append_log(
        &cfg.keeper_log_file,
        &format!(
            "keeper up (tick={TICK_SECONDS}s, warp={})",
            if warp_bin.is_some() { "found" } else { "none" }
        ),
    );
    heartbeat(&cfg);
    let port = cfg.service_port;

    {
        let c = cfg.clone();
        thread::spawn(move || proxy_watchdog(c, port));
    }
    if let Some(wb) = warp_bin.clone() {
        let c = cfg.clone();
        thread::spawn(move || warp_path_watch(c, wb));
    }
    for _ in 0..40 {
        if port_listening(port) {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }

    loop {
        heartbeat(&cfg);
        if cfg.openhop_off_file.is_file() {
            return 0;
        }
        let mode = egress_mode(&cfg);
        if matches!(mode.as_str(), "warp" | "clean") {
            if warp_bin.is_some() && !keeper_paused(&cfg) {
                ensure_connected(&cfg, warp_bin.as_deref());
            }
        } else if mode == "tor" {
            if crate::tor::get_active_tor_target().is_none() {
                let _ = crate::tor::start_portable_tor(&cfg);
            }
        }
        thread::sleep(Duration::from_secs(TICK_SECONDS));
    }
}
