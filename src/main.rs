//! DeepSeek Heaven — a low-RAM Rust build based on openhop, fixed and better.
//! Author: @godlyleon1337

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(dead_code)]

mod guard;
mod helper;
mod keeper;
mod net;
mod oc;
mod pacing;
mod probe;
mod proxy;
mod sqlite;
mod tor;
mod ui;
mod util;
mod warp;
mod win;

use std::env;
use std::os::windows::process::CommandExt;
use std::process::Command;

use util::Cfg;

const DEFAULT_PORT: u16 = 41987;

/// `--lane [args...]`: run the official OpenCode CLI through a temporary local proxy (the `opencode` shim).
fn run_lane(cfg: &Cfg, args: &[String]) -> i32 {
    let Some(cli) = oc::find_opencode_cli(cfg) else {
        eprintln!("DeepSeek Heaven: OpenCode CLI not found");
        return 1;
    };
    let info = args.iter().any(|a| {
        matches!(a.as_str(), "--help" | "-h" | "--version" | "-v" | "--completions")
            || a.starts_with("--completions=")
    });
    let first_pos = args.iter().find(|a| !a.starts_with('-'));
    let no_tunnel = info
        || first_pos
            .map(|a| matches!(a.as_str(), "service" | "upgrade" | "update" | "uninstall" | "debug"))
            .unwrap_or(false);
    let off = cfg.openhop_off_file.is_file();
    let mut launch_args = args.to_vec();
    if !off
        && !no_tunnel
        && !launch_args
            .iter()
            .any(|a| a == "--standalone" || a == "--server" || a.starts_with("--server="))
    {
        launch_args.insert(0, "--standalone".to_string());
    }
    let mut cmd = Command::new(&cli);
    cmd.args(&launch_args);
    if !win::has_console() {
        // No visible console to inherit (spawned from the GUI): never pop one for the CLI.
        cmd.creation_flags(win::CREATE_NO_WINDOW);
    }
    if !off && !no_tunnel {
        match proxy::start_proxy_server(cfg, 0) {
            Ok(port) => {
                cmd.env_clear();
                cmd.envs(net::proxy_env(port, None));
            }
            Err(e) => {
                eprintln!("DeepSeek Heaven: couldn't start the lane proxy: {e}");
                return 1;
            }
        }
    }
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("DeepSeek Heaven: couldn't start OpenCode: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut port: u16 = env::var("OPENHOP_RS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    let mut upstream = env::var("OPENHOP_RS_UPSTREAM").unwrap_or_else(|_| "127.0.0.1:40000".into());
    let mut mode_tray = false;
    let mut mode_window = false;
    let mut mode_guard = false;
    let mut mode_keeper = false;
    let mut mode_proxy = false;
    let mut mode_lane = false;
    let mut mode_selftest_probe = false;
    let mut watchdog_pid: Option<u32> = None;
    let mut model_arg = String::new();
    let mut autostart = false;
    let mut lane_args: Vec<String> = Vec::new();
    for (idx, a) in args.iter().enumerate().skip(1) {
        if mode_lane {
            lane_args.push(a.clone());
            continue;
        }
        match a.as_str() {
            "--tray" => mode_tray = true,
            "--window" => mode_window = true,
            "--guard" => mode_guard = true,
            "--keeper" => mode_keeper = true,
            "--proxy" => mode_proxy = true,
            "--lane" => mode_lane = true,
            "--selftest-probe" => mode_selftest_probe = true,
            "--autostart" => autostart = true,
            _ => {}
        }
        let _ = idx;
    }
    let mut i = 1;
    while i < args.len() && !mode_lane {
        match args[i].as_str() {
            "--helper-watchdog" if i + 1 < args.len() => {
                watchdog_pid = args[i + 1].parse().ok();
                i += 1;
            }
            "--port" if i + 1 < args.len() => {
                port = args[i + 1].parse().unwrap_or(port);
                i += 1;
            }
            "--upstream" if i + 1 < args.len() => {
                upstream = args[i + 1].clone();
                i += 1;
            }
            "--model" if i + 1 < args.len() => {
                model_arg = args[i + 1].clone();
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    if mode_lane || mode_selftest_probe {
        win::attach_console_if_needed();
    }
    let data_dir = env::var_os("OPENHOP_RS_DATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| util::local_appdata().join("openhop-rs"));
    let _ = std::fs::create_dir_all(&data_dir);
    let cfg = match Cfg::init(data_dir, port, upstream) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("init failed: {e}");
            std::process::exit(1);
        }
    };
    if let Some(pid) = watchdog_pid {
        helper::watchdog(&cfg, pid);
        std::process::exit(0);
    }
    if mode_selftest_probe {
        // Dev self-test: run the real hidden IP-test chat through a local proxy and print the verdict.
        let model = if model_arg.is_empty() { "opencode/deepseek-v4.1-flash-free".to_string() } else { model_arg };
        match proxy::start_proxy_server(&cfg, port) {
            Ok(bound) => {
                let (verdict, note) = probe::check_ip(&cfg, &model, "", 50.0);
                println!("probe via 127.0.0.1:{bound} model={model}: {verdict} — {note}");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("proxy bind failed: {e}");
                std::process::exit(1);
            }
        }
    }
    let explicit_mode = mode_window || mode_guard || mode_keeper || mode_proxy || mode_lane;
    if !explicit_mode {
        // Normal launch (double-click) or `--tray --autostart`: tray + background supervisor.
        // A bare launch also opens the window.
        mode_tray = true;
    }
    let status = if mode_lane {
        run_lane(&cfg, &lane_args)
    } else if mode_window {
        ui::run_window(cfg);
        0
    } else if mode_guard {
        guard::run_guard_standalone(cfg)
    } else if mode_keeper {
        keeper::run_keeper(cfg)
    } else if mode_proxy {
        proxy::run_proxy_process(cfg, port)
    } else {
        let show_window = args.len() <= 1;
        ui::run_supervisor(cfg, mode_tray, autostart, show_window);
        0
    };
    std::process::exit(status);
}
